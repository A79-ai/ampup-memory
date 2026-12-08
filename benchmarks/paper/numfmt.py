"""Number formatting shared by gen_numbers.py and gen_figures.py."""
from __future__ import annotations

import re
from decimal import ROUND_HALF_UP, Decimal

MINUS_TEX = r"\ensuremath{-}"
MINUS_TXT = "\u2212"


def _dec(v) -> Decimal:
    return Decimal(str(v))


def fmt1(v) -> str:
    """One decimal, exactly as stored (refuses to re-round)."""
    d = _dec(v)
    q = d.quantize(Decimal("0.1"), rounding=ROUND_HALF_UP)
    assert q == d, f"value {v} has more than one decimal; numbers.json should store it rounded"
    return str(q)


def signed(v, minus=MINUS_TEX) -> str:
    s = fmt1(v)
    d = _dec(v)
    if d > 0:
        return "+" + s
    if d < 0:
        return minus + s.lstrip("-")
    return s


def ci(lo, hi, minus=MINUS_TEX) -> str:
    return f"[{signed(lo, minus)}, {signed(hi, minus)}]"


def sig3(d: Decimal) -> str:
    """Three significant figures (pads only; stored costs are already 3 s.f.)."""
    if d == 0:
        return "0"
    q = d.quantize(Decimal(1).scaleb(d.adjusted() - 2), rounding=ROUND_HALF_UP)
    assert q == d.normalize() or q == d, f"cost {d} needs re-rounding"
    return format(q, "f")


def cents(usd) -> str:
    return sig3(_dec(usd) * 100)


def intc(v) -> str:
    return f"{int(v):,}"


DIGITS = "Zero One Two Three Four Five Six Seven Eight Nine".split()


def camel(s: str) -> str:
    out = []
    for tok in re.split(r"[^A-Za-z0-9]+", s):
        if not tok:
            continue
        tok = "".join(DIGITS[int(c)] if c.isdigit() else c for c in tok)
        out.append(tok[0].upper() + tok[1:])
    return "".join(out)


