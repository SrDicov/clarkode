#!/usr/bin/env bash
# Suite de pruebas de la calculadora científica.
# Uso: ./run_tests.sh            (usa ./calculadora)
#      BIN=/ruta/bin ./run_tests.sh

set -uo pipefail

BIN=${BIN:-./calculadora}
pass=0; fail=0

# --- comprobaciones de resultado exacto -------------------------------
ok() { # expr  esperado
    local got rc
    got=$("$BIN" "$1" 2>&1); rc=$?
    if [[ "$got" == "= $2" && $rc -eq 0 ]]; then
        pass=$((pass+1))
    else
        fail=$((fail+1))
        printf 'FALLO  %-24s esperado "= %s"  obtenido "%s" (rc=%d)\n' "$1" "$2" "$got" "$rc"
    fi
}

# --- comprobaciones de error ------------------------------------------
err() { # expr  fragmento del mensaje
    local got rc
    got=$("$BIN" "$1" 2>&1); rc=$?
    if [[ "$got" == *"$2"* && $rc -eq 1 ]]; then
        pass=$((pass+1))
    else
        fail=$((fail+1))
        printf 'FALLO  %-24s esperado error con "%s"  obtenido "%s" (rc=%d)\n' "$1" "$2" "$got" "$rc"
    fi
}

echo "== aritmética y precedencia =="
ok "1+1"                2
ok "2+3*4"              14
ok "(2+3)*4"            20
ok "10-2-3"             5
ok "100/5/2"            10
ok "10/4"               2.5
ok "10%4"               2
ok "-7%3"               -1
ok "2^10"               1024
ok "2**10"              1024
ok "2^3^2"              512
ok "2^-1"               0.5
ok "2^0.5"              1.41421356237
ok "-2^2"               -4
ok "(-2)^2"             4
ok "-2^-2"              -0.25
ok "3--2"               5
ok "3---2"              1
ok "---3"               -3
ok "--5"                5
ok "+5"                 5
ok "-0"                 0
ok "0*-1"               0
ok "((2))"              2
ok "1/(1/3)"            3
ok "0.1+0.2"            0.3

echo "== literales numéricos =="
ok ".5+1"               1.5
ok "5."                 5
ok "1e3+1"              1001
ok "1e-3"               0.001
ok "2e"                 5.43656365692
ok "1e-400"             0

echo "== multiplicación implícita =="
ok "2pi"                6.28318530718
ok "3(4+1)"             15
ok "(2)(3)"             6
ok "2(3)(4)"            24
ok "2sin(pi/6)"         1
ok "(2)pi"              6.28318530718
ok "2e"                 5.43656365692
ok "tau/pi"             2

echo "== funciones =="
ok "sqrt(16)"           4
ok "sqrt(2)^2"          2
ok "cbrt(-27)"          -3
ok "exp(0)"             1
ok "ln(e)"              1
ok "log(1000)"          3
ok "log10(100)"         2
ok "log2(1024)"         10
ok "abs(-7.5)"          7.5
ok "floor(-3.5)"        -4
ok "ceil(-3.5)"         -3
ok "round(2.5)"         3
ok "trunc(-2.7)"        -2
ok "sin(0)"             0
ok "cos(0)"             1
ok "sin(pi/2)"          1
ok "cos(pi)"            -1
ok "tan(0)"             0
ok "asin(1)"            1.57079632679
ok "acos(0)"            1.57079632679
ok "atan(1)"            0.785398163397
ok "sinh(0)"            0
ok "cosh(0)"            1
ok "tanh(0)"            0
ok "asinh(1)"           0.88137358702
ok "acosh(1)"           0
ok "atanh(0.5)"         0.549306144334
ok "sin(0.5)"           0.479425538604
ok "-sin(pi/6)"         -0.5
ok "sin 2"              0.909297426826

echo "== mayúsculas / constantes =="
ok "SIN(pi/2)"          1
ok "Sqrt(9)"            3
ok "Pi"                 3.14159265359
ok "E"                  2.71828182846
ok "2PI"                6.28318530718

echo "== errores detectados =="
err "1/0"               "división por cero"
err "5%0"               "módulo por cero"
err "0/0"               "división por cero"
err "(2+3"              "paréntesis desbalanceados"
err "2+3)"              "paréntesis desbalanceados"
err "((2)"              "paréntesis desbalanceados"
err "sin("              "expresión incompleta"
err ""                  "expresión vacía"
err "   "               "expresión vacía"
err "2 3"               "falta un operador"
err "foo(1)"            "símbolo desconocido"
err "2+"                "expresión incompleta"
err "2*"                "expresión incompleta"
err "*3"                "no tiene operando"
err "2+*3"              "no tiene operando"
err "()"                "inesperado"
err "sin"               "expresión incompleta"
err "@"                 "carácter no reconocido"
err "2#3"               "carácter no reconocido"
err "1,5"               "carácter no reconocido"
err "1e400"             "demasiado grande"
err "sqrt(-4)"          "resultado indefinido"
err "ln(-1)"            "resultado indefinido"
err "asin(2)"           "resultado indefinido"
err "exp(1000)"         "desbordamiento"
err "1e308*10"          "desbordamiento"
err "log(0)"            "desbordamiento"

echo "== modo interactivo =="
repl_ok() { # entrada  esperado-en-salida
    local out
    out=$(printf '%b' "$1" | "$BIN" 2>&1)
    if [[ "$out" == *"$2"* ]]; then
        pass=$((pass+1))
    else
        fail=$((fail+1))
        printf 'FALLO  REPL %-30s esperado "%s"\n%s\n' "${1//\\n/;}" "$2" "$out"
    fi
}

repl_ok 'deg\nsin(30)\nquit\n'            "= 0.5"
repl_ok 'deg\nasin(0.5)\nquit\n'          "= 30"
repl_ok 'rad\nsin(pi/2)\nquit\n'          "= 1"
repl_ok '2+3\nans*2\nquit\n'              "= 10"
repl_ok '1/0\n7\nquit\n'                  "división por cero"
repl_ok '1/0\nans\nquit\n'                "= 0"
repl_ok '2\nhelp\nquit\n'                 "Constantes"
repl_ok 'q\n'                             "calc>"
repl_ok '2+2\n'                           "= 4"

# tras un error, 'ans' conserva el último valor válido
out=$(printf '6*7\n1/0\nans+1\nquit\n' | "$BIN" 2>&1)
if [[ "$out" == *"= 43"* ]]; then pass=$((pass+1)); else
    fail=$((fail+1)); printf 'FALLO  ans tras error\n%s\n' "$out"; fi

echo
echo "----------------------------------------"
printf 'Pasadas: %d   Fallidas: %d\n' "$pass" "$fail"
[[ $fail -eq 0 ]] || exit 1
