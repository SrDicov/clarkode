#!/usr/bin/env python3
"""Test diferencial: compara la calculadora C con Python.

Genera expresiones aritméticas aleatorias y calcula el valor esperado con
el módulo `ast` de Python, sustituyendo `%` por math.fmod (semántica de C,
no la de Python) y `^`/`**` por evaluaciones acotadas para evitar inf.

Uso: ./diff_test.py [N] [SEMILLA]
"""

import ast
import math
import random
import subprocess
import sys

BIN = sys.argv[3] if len(sys.argv) > 3 else "./calculadora"
N = int(sys.argv[1]) if len(sys.argv) > 1 else 800
SEED = int(sys.argv[2]) if len(sys.argv) > 2 else 7


class ToC(ast.NodeTransformer):
    """Reescribe el AST para que se comporte como el evaluador en C."""

    def visit_BinOp(self, node):
        self.generic_visit(node)
        if isinstance(node.op, ast.Mod):
            return ast.Call(func=ast.Name(id="fmod", ctx=ast.Load()),
                            args=[node.left, node.right], keywords=[])
        return node


def gen(rng, depth=0):
    if depth > 3 or rng.random() < 0.35:
        return rng.choice(["1", "2", "3", "4", "5", "6", "7", "8", "9"])
    r = rng.random()
    if r < 0.60:
        return f"{gen(rng, depth+1)} {rng.choice(['+','-','*','/','%'])} {gen(rng, depth+1)}"
    if r < 0.80:                       # potencia acotada: evita inf/NaN
        return f"({gen(rng, depth+1)}) ^ {rng.choice(['0','1','2','3'])}"
    if r < 0.90:
        return f"({gen(rng, depth+1)})"f""
    return f"-({gen(rng, depth+1)})"


def expected(expr_c):
    """Valor esperado según Python, o None si debe dar error."""
    src = expr_c.replace("^", "**")
    tree = ast.parse(src, mode="eval")
    tree = ast.fix_missing_locations(ToC().visit(tree))
    try:
        v = eval(compile(tree, "<x>", "eval"),
                 {"__builtins__": {}}, {"fmod": math.fmod})
    except ZeroDivisionError:
        return "error"
    except Exception:
        return None
    if isinstance(v, complex) or math.isnan(v) or math.isinf(v):
        return None
    return v


def main():
    rng = random.Random(SEED)
    checked = skipped = bad = 0
    for _ in range(N):
        expr = gen(rng)
        try:
            exp = expected(expr)
        except (SyntaxError, ValueError):
            skipped += 1
            continue
        if exp is None:
            skipped += 1
            continue

        p = subprocess.run([BIN, expr], capture_output=True, text=True)
        out = p.stdout.strip()
        if exp == "error":
            if p.returncode == 1:
                checked += 1
            else:
                bad += 1
                print(f"FALLO {expr!r}: esperaba error, obtuve {out!r}")
            continue
        if not out.startswith("= ") or p.returncode != 0:
            bad += 1
            print(f"FALLO {expr!r}: esperaba {exp!r}, obtuve {out!r} {p.stderr.strip()}")
            continue
        got = float(out[2:])
        if math.isclose(got, exp, rel_tol=1e-11, abs_tol=1e-12):
            checked += 1
        else:
            bad += 1
            print(f"FALLO {expr!r}: esperaba {exp!r}, obtuve {got!r}")

    print(f"\nDiferencial: {checked} comprobadas, {skipped} omitidas, {bad} fallos")
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
