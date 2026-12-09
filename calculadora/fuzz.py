#!/usr/bin/env python3
"""Fuzzing de la calculadora.

Dos fases:
  1) Un proceso por expresión aleatoria (binario con ASan/UBSan): busca
     crashes, fugas y comportamiento indefinido.
  2) Un único proceso en modo interactivo alimentado con miles de líneas:
     verifica que el REPL sobrevive a toda la basura y llega a 'quit'.

Uso: ./fuzz.py [ITERACIONES] [SEMILLA]
"""

import random
import subprocess
import sys
from concurrent.futures import ThreadPoolExecutor

BIN = sys.argv[3] if len(sys.argv) > 3 else "./calculadora_asan"
ITER = int(sys.argv[1]) if len(sys.argv) > 1 else 1500
SEED = int(sys.argv[2]) if len(sys.argv) > 2 else 12345

ATOMS = ["0", "1", "2", "3", "7", "10", ".5", "5.", "1e3", "1e-3", "1e400",
         "1e-400", "0x10", "pi", "tau", "e", "ans", "sin", "cos", "tan",
         "asin", "acos", "atan", "sinh", "sqrt", "cbrt", "exp", "ln", "log",
         "log2", "abs", "floor", "ceil", "round", "trunc", "foo", "SIN", "Pi"]
OPS = ["+", "-", "*", "/", "%", "^", "**"]
JUNK = ["@", "#", "$", "&", "!", ",", ";", ":", "[", "]", "{", "}", "\\",
        '"', "'", "?", "|", "~", "`"]


def rand_expr(rng: random.Random) -> str:
    """Mezcla de expresiones estructuradas y basura aleatoria."""
    kind = rng.random()
    if kind < 0.45:                      # ruido puro
        alphabet = ATOMS + OPS + JUNK + ["(", ")", " "]
        return "".join(rng.choice(alphabet) for _ in range(rng.randint(1, 12)))
    if kind < 0.75:                      # expresión bien formada al azar
        def gen(depth=0):
            if depth > 3 or rng.random() < 0.35:
                return rng.choice(["0", "1", "2", "3", "pi", "e", "ans", "1e-400"])
            r = rng.random()
            if r < 0.35:
                return "(" + gen(depth + 1) + " " + rng.choice(OPS) + " " + gen(depth + 1) + ")"
            if r < 0.5:
                return "-" + gen(depth + 1)
            return rng.choice(["sin", "cos", "sqrt", "abs", "ln", "log", "exp",
                               "atan", "floor"]) + "(" + gen(depth + 1) + ")"
        return gen()
    if kind < 0.9:                       # operadores encadenados
        return "".join(rng.choice(OPS + [" ", "", "("]) for _ in range(rng.randint(1, 8))) + rng.choice(ATOMS)
    return rng.choice(ATOMS)             # token suelto


def run_one(expr: str) -> str | None:
    p = subprocess.run([BIN, expr], capture_output=True, text=True, timeout=60)
    err = p.stderr
    crashed = (p.returncode < 0 or p.returncode >= 128
               or "AddressSanitizer" in err or "runtime error" in err
               or "Sanitizer" in err)
    if crashed:
        return f"CRASH rc={p.returncode} expr={expr!r}\n{err[:800]}"
    return None


def main() -> int:
    rng = random.Random(SEED)
    exprs = [rand_expr(rng) for _ in range(ITER)]
    print(f"Fase 1: {ITER} expresiones aleatorias (semilla {SEED}) ...")
    problems = []
    with ThreadPoolExecutor(max_workers=8) as pool:
        for res in pool.map(run_one, exprs):
            if res:
                problems.append(res)
    for p in problems[:10]:
        print(p)

    print("Fase 2: 3000 líneas por el modo interactivo ...")
    lines = "\n".join(rand_expr(rng) for _ in range(3000)) + "\nquit\n"
    p = subprocess.run([BIN], input=lines, capture_output=True, text=True, timeout=120)
    crashed = (p.returncode < 0 or p.returncode >= 128
               or "Sanitizer" in p.stderr or "runtime error" in p.stderr)
    if crashed or "calc>" not in p.stdout:
        problems.append(f"CRASH en modo interactivo rc={p.returncode}\n{p.stderr[:800]}")

    if problems:
        print(f"\n{len(problems)} problema(s) encontrado(s)")
        return 1
    print("\nOK: sin crashes, ni fugas, ni UB.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
