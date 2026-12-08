#!/usr/bin/env python3
"""Check that every result-like number in the built paper comes from numbers.tex.

Two checks:

1. PDF check. Extract the text of the built PDF (pdftotext, page by page; pypdf as a
   fallback), drop everything from the "References" heading on, and remove, by
   context only, the things that are not results:
     * the running page number at the foot of each page;
     * section headings ("4.1 Main results"), taken from the .tex sources;
     * cross-references ("Figure 5", "Table 2", "Sections 4 to 6") and citation
       brackets ("[12, 27]");
     * names that contain digits (model versions such as "Haiku 5.5", "GPT-4o",
       "terminus-2", "text-embedding-3-small", "tau^2-bench", commit hashes, URLs,
       ALFWorld object ids such as "microwave 1");
     * method settings declared in settings.tex, matched as whole phrases
       ("batches of 60 tasks"); every hit is listed in the report.
   Every remaining number token must equal (after removing its sign and thousands
   separators) a number token in the body of some \\newcommand in numbers.tex.
   Anything else is reported with its context.

2. Source lint. sections/*.tex, figures/*.tex (except the TikZ diagram) and tables/*.tex
   (except data.tex: URLs, commit ids, file names) must contain no digit at all outside \\ref, \\label,
   \\cite, \\input, \\includegraphics, \\url, comments and lengths: a result number
   can only enter the paper through a macro.

Also fails on an em dash (U+2014) anywhere in the PDF text or a '---' in the sources.

Usage: python3 check.py [main.pdf]
Exit code 0 when clean.
"""
from __future__ import annotations

import glob
import os
import re
import shutil
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
PDF = sys.argv[1] if len(sys.argv) > 1 else os.path.join(HERE, "ampup-memory-outcome-learned-agent-memory.pdf")

NUM = re.compile(r"(?<![\w.])[+\-\u2212]?\d+(?:,\d{3})*(?:\.\d+)?")

# Names that contain digits. Stripped before tokenizing; counted in the report.
NAME_PATTERNS = [
    r"(?:Claude\s+)?(?:Haiku|Sonnet|Opus)\s+\d+(?:\.\d+)?",
    r"GPT-\d+(?:\.\d+)?o?(?:\s+(?:Sol|Luna))?",
    r"gpt-4o-\d{4}-\d{2}-\d{2}",
    r"terminus-\d",
    r"text-embedding-\d-small",
    r"bge-small-en-v\d+\.\d+",
    r"\u03c4\s*2\s*-?\s*bench",          # tau^2-bench as typeset (superscript becomes " 2 ")
    r"\u03c4\u00b2",
    r"\bF1\b",
    r"microwave \d",
    r"https?://\S+|\b(?:github\.com|huggingface\.co)/\S+",
    r"\b(?=[0-9a-f]*\d)(?=[0-9a-f]*[a-f])[0-9a-f]{7,40}\b",  # commit hashes
]

XREF = re.compile(
    r"\b(?:Figures?|Fig\.|Tables?|Sections?|Section|Algorithm|Appendix|Eq\.)\s*\(?\d+(?:\.\d+)*\)?"
    r"(?:\s*(?:,|and|to|–|-)\s*\(?\d+(?:\.\d+)*\)?)*"
)
CITE = re.compile(r"\[\d+(?:\s*[,–-]\s*\d+)*\]")


def norm(tok: str) -> str:
    return tok.lstrip("+-\u2212").replace(",", "")


def macro_bodies(path: str) -> dict[str, str]:
    out = {}
    for line in open(path, encoding="utf-8"):
        m = re.match(r"\\newcommand\{\\([A-Za-z]+)\}\{(.*)\}\s*(?:%.*)?$", line.strip())
        if m:
            out[m.group(1)] = m.group(2)
    return out


def pdf_pages(path: str) -> list[str]:
    if shutil.which("pdftotext") and shutil.which("pdfinfo"):
        info = subprocess.run(["pdfinfo", path], capture_output=True, text=True, check=True).stdout
        n = int(re.search(r"Pages:\s+(\d+)", info).group(1))
        return [subprocess.run(["pdftotext", "-f", str(i), "-l", str(i), "-enc", "UTF-8", path, "-"],
                               capture_output=True, text=True, check=True).stdout for i in range(1, n + 1)]
    from pypdf import PdfReader  # fallback

    return [p.extract_text() or "" for p in PdfReader(path).pages]


def headings() -> list[str]:
    titles = []
    for f in sorted(glob.glob(os.path.join(HERE, "sections", "*.tex"))) + [os.path.join(HERE, "main.tex")]:
        for m in re.finditer(r"\\(?:sub)*section\*?\{([^{}]*)\}", open(f, encoding="utf-8").read()):
            t = m.group(1).replace("~", " ")
            t = re.sub(r"\\tautwo\{\}", "\u03c4", t)
            titles.append(t)
    return titles


def main() -> int:
    ok = True
    numbers = macro_bodies(os.path.join(HERE, "numbers.tex"))
    settings = macro_bodies(os.path.join(HERE, "settings.tex"))
    allowed = {}
    for k, body in numbers.items():
        for t in NUM.findall(body):
            allowed.setdefault(norm(t), k)

    pages = pdf_pages(PDF)
    print(f"PDF: {os.path.basename(PDF)}, {len(pages)} pages")
    for i, p in enumerate(pages, 1):
        lines = p.rstrip().split("\n")
        if lines and lines[-1].strip() == str(i):
            lines = lines[:-1]
        pages[i - 1] = "\n".join(lines)
    text = "\n".join(pages)

    if "\u2014" in text:
        ok = False
        for m in re.finditer("\u2014", text):
            print("EM DASH:", repr(text[max(0, m.start() - 40): m.end() + 40]))

    cut = [m.start() for m in re.finditer(r"(?m)^\s*References\s*$", text)]
    if cut:
        text = text[: cut[-1]]
        print("Checked: everything before the References heading (the bibliography is not checked).")
    else:
        print("WARNING: no References heading found; checking the whole text.")

    text = text.replace("\u00ad", "").replace("\ufb01", "fi").replace("\ufb02", "fl")
    text = re.sub(r"(\d)-\n(\d)", r"\1-\2", text)

    counts = {}
    for title in headings():
        rx = r"(?<![\w.])(?:\d+(?:\.\d+)*|[A-Z](?:\.\d+)*)\s+" + re.escape(title).replace(r"\ ", r"\s+")
        text, n = re.subn(rx, " ", text)
        counts["section headings"] = counts.get("section headings", 0) + n

    for name, body in settings.items():
        rx = re.escape(body).replace(r"\ ", r"\s+")
        text, n = re.subn(rx, " ", text)
        if n:
            counts[f"setting \\{name} ({body})"] = n

    for rx in NAME_PATTERNS:
        text, n = re.subn(rx, " ", text)
        counts["names with digits"] = counts.get("names with digits", 0) + n
    text, n = XREF.subn(" ", text)
    counts["cross-references"] = n
    text, n = CITE.subn(" ", text)
    counts["citation brackets"] = n

    good = 0
    bad = []
    for m in NUM.finditer(text):
        t = m.group(0)
        if norm(t) in allowed:
            good += 1
        else:
            ctx = text[max(0, m.start() - 50): m.end() + 30].replace("\n", " ")
            bad.append((t, ctx))

    print(f"Numbers produced by numbers.tex: {good} occurrences ({len(numbers)} macros defined).")
    print("Removed by context (not results):")
    for k, v in counts.items():
        print(f"  {k}: {v}")
    if bad:
        ok = False
        print(f"\nNUMBERS NOT PRODUCED BY numbers.tex: {len(bad)}")
        for t, ctx in bad:
            print(f"  {t!r:>10}  ...{ctx}...")
    else:
        print("PDF check: clean (no result-like number outside numbers.tex).")

    # ---- source lint --------------------------------------------------------
    lint_bad = []
    lint_files = sorted(glob.glob(os.path.join(HERE, "sections", "*.tex")))
    # figure sources too, except the TikZ diagram (its coordinates are drawing positions, not text)
    lint_files += [f for f in sorted(glob.glob(os.path.join(HERE, "figures", "*.tex")))
                   if os.path.basename(f) != "arch.tex"]
    # generated tables too, except the dataset table (URLs, commit ids and file names, not results)
    lint_files += [f for f in sorted(glob.glob(os.path.join(HERE, "tables", "*.tex")))
                   if os.path.basename(f) != "data.tex"]
    for f in lint_files:
        src = open(f, encoding="utf-8").read()
        if "---" in src:
            lint_bad.append((os.path.basename(f), "---", "em dash in source"))
        s = re.sub(r"(?<!\\)%.*", "", src)
        s = re.sub(r"\\(?:ref|eqref|label|cite[pt]?|nocite|input|url|href|includegraphics|autoref|Cref|cref)"
                   r"(?:\[[^\]]*\])?\{[^}]*\}", " ", s)
        s = re.sub(r"-?\d*\.?\d+\s*(?:pt|em|ex|cm|mm|in|bp)\b", " ", s)
        s = re.sub(r"-?\d*\.?\d+\s*\\(?:linewidth|textwidth|columnwidth|hsize|baselineskip)", " ", s)
        s = re.sub(r"\\(?:multicolumn|multirow)\{\d+\}", " ", s)
        s = re.sub(r"#\d|\]\[\d\]\{|\}\[\d\]\{", " ", s)                 # macro parameters and arity
        s = re.sub(r"\b(?:black|white|ampblue|gray)!\d+", " ", s)     # colour mixes
        s = re.sub(r"\{0?\.\d+\\linewidth\}|\{\d?\.\d+\}", " ", s)       # minipage widths
        s = re.sub(r"\\cmidrule(?:\([a-z]*\))?\{\d+-\d+\}", " ", s)
        s = re.sub(r"\\begin\{(?:tabular\*?|tabularx)\}(?:\{[^}]*\})?\{[^}]*\}", " ", s)
        for m in NUM.finditer(s):
            ctx = s[max(0, m.start() - 40): m.end() + 20].replace("\n", " ")
            lint_bad.append((os.path.basename(f), m.group(0), ctx))
    if lint_bad:
        ok = False
        print(f"\nSOURCE LINT: {len(lint_bad)} digit(s) typed in the sources")
        for f, t, ctx in lint_bad:
            print(f"  {f}: {t!r}  ...{ctx}...")
    else:
        print("Source lint: clean (sections/, figures/ and tables/ type no digits; numbers enter only through macros).")

    print("\nRESULT:", "CLEAN" if ok else "NOT CLEAN")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
