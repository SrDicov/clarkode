/*
 * calculadora.c — Calculadora científica de línea de comandos en C.
 *
 * Características:
 *   - Operadores: + - * / % ^ (y ** como alias de ^)
 *   - Paréntesis anidados y menos unario (-2^2 = -4)
 *   - Multiplicación implícita: 2pi, 3(4+1), 2sin(0.5)
 *   - Funciones: sin cos tan asin acos atan, sinh cosh tanh y sus inversas,
 *     sqrt cbrt exp ln log(=log10) log2 abs floor ceil round trunc
 *   - Constantes: pi, tau, e, ans (último resultado)
 *   - Modo grados/radianes en tiempo de ejecución
 *
 * Compilar:  make   (o: cc -std=c11 -O2 -Wall -Wextra -o calculadora calculadora.c -lm)
 * Uso:       ./calculadora "2*sin(pi/6)+1"
 *            ./calculadora          (modo interactivo)
 * Pruebas:   make check   (suite + ASan/UBSan + fuzzing + diferencial con Python)
 *
 * Limitaciones conocidas:
 *   - El separador decimal es el punto; "1,5" se rechaza (no hay ambigüedad
 *     posible: la coma podría ser también separador de miles).
 *   - strtod() acepta literales hexadecimales: "0x10" se evalúa como 16.
 *   - Límite de 1024 tokens por expresión (más de ~500 paréntesis anidados
 *     dan "expresión demasiado larga").
 */

#define _GNU_SOURCE

#include <ctype.h>
#include <errno.h>
#include <math.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define CALC_PI 3.14159265358979323846
#define CALC_E  2.71828182845904523536

#define MAX_TOKENS 1024
#define MAX_LINE   4096

/* ---------------------------------------------------------------- estado */

static int    g_deg = 0;   /* 1 = grados, 0 = radianes */
static double g_ans = 0.0; /* último resultado             */
static char   g_err[256];  /* último mensaje de error      */

/* Devuelve 0 tras registrar un error: útil como "return fail(...)". */
static int fail(const char *fmt, ...)
{
    va_list ap;
    va_start(ap, fmt);
    vsnprintf(g_err, sizeof g_err, fmt, ap);
    va_end(ap);
    return 0;
}

/* ------------------------------------------------------------- funciones */

typedef double (*UnaryFn)(double);

typedef struct {
    const char *name;
    UnaryFn     fn;
} FuncDef;

/* Trigonometría con conversión según el modo activo. */
static double f_sin(double x)  { return sin(g_deg ? x * CALC_PI / 180.0 : x); }
static double f_cos(double x)  { return cos(g_deg ? x * CALC_PI / 180.0 : x); }
static double f_tan(double x)  { return tan(g_deg ? x * CALC_PI / 180.0 : x); }
static double f_asin(double x) { double r = asin(x); return g_deg ? r * 180.0 / CALC_PI : r; }
static double f_acos(double x) { double r = acos(x); return g_deg ? r * 180.0 / CALC_PI : r; }
static double f_atan(double x) { double r = atan(x); return g_deg ? r * 180.0 / CALC_PI : r; }

static const FuncDef g_funcs[] = {
    { "sin",   f_sin   }, { "cos",   f_cos   }, { "tan",   f_tan   },
    { "asin",  f_asin  }, { "acos",  f_acos  }, { "atan",  f_atan  },
    { "sinh",  sinh    }, { "cosh",  cosh    }, { "tanh",  tanh    },
    { "asinh", asinh   }, { "acosh", acosh   }, { "atanh", atanh   },
    { "sqrt",  sqrt    }, { "cbrt",  cbrt    }, { "exp",   exp     },
    { "ln",    log     }, { "log",   log10   }, { "log10", log10   }, { "log2", log2 },
    { "abs",   fabs    }, { "floor", floor   }, { "ceil",  ceil    },
    { "round", round   }, { "trunc", trunc   },
};

static const FuncDef *lookup_func(const char *name)
{
    for (size_t i = 0; i < sizeof g_funcs / sizeof g_funcs[0]; i++)
        if (strcmp(g_funcs[i].name, name) == 0)
            return &g_funcs[i];
    return NULL;
}

static int lookup_const(const char *name, double *out)
{
    if (strcmp(name, "pi")  == 0) { *out = CALC_PI;       return 1; }
    if (strcmp(name, "tau") == 0) { *out = 2.0 * CALC_PI; return 1; }
    if (strcmp(name, "e")   == 0) { *out = CALC_E;        return 1; }
    if (strcmp(name, "ans") == 0) { *out = g_ans;         return 1; }
    return 0;
}

/* ---------------------------------------------------------------- léxico */

typedef enum { T_NUM, T_IDENT, T_OP, T_LPAREN, T_RPAREN } TokType;

typedef struct {
    TokType type;
    double  num;
    char    name[32];
    char    op;
} Token;

/* Convierte el texto en tokens (insertando '*' donde hay yuxtaposición). */
static int tokenize(const char *s, Token *tok, int max, int *ntok)
{
    int         n = 0;
    const char *p = s;
    int         prev_value = 0;      /* el token anterior cierra un valor */
    TokType     prev_type  = T_OP;

    while (*p) {
        if (isspace((unsigned char)*p)) { p++; continue; }

        Token t;
        memset(&t, 0, sizeof t);
        int starts_value = 0;

        if (isdigit((unsigned char)*p) ||
            (*p == '.' && isdigit((unsigned char)p[1]))) {
            char  *end;
            double v;
            errno    = 0;
            v        = strtod(p, &end);
            if (end == p)
                return fail("número no válido cerca de «%s»", p);
            /* ERANGE por desbordamiento vuelve ±HUGE_VAL: eso sí es un error.
             * ERANGE por subdesbordamiento (p.ej. 1e-400 -> 0) es válido. */
            if (errno == ERANGE && isinf(v))
                return fail("número demasiado grande: %s", p);
            t.type = T_NUM;
            t.num  = v;
            p      = end;
            starts_value = 1;
        } else if (isalpha((unsigned char)*p) || *p == '_') {
            size_t i = 0;
            /* Los nombres se normalizan a minúsculas: SIN, Pi, ANS funcionan. */
            while ((isalnum((unsigned char)*p) || *p == '_') && i + 1 < sizeof t.name)
                t.name[i++] = (char)tolower((unsigned char)*p++);
            t.name[i] = '\0';
            t.type    = T_IDENT;
            starts_value = 1;
        } else if (*p == '(') {
            t.type = T_LPAREN;
            p++;
            starts_value = 1;
        } else if (*p == ')') {
            if (!prev_value)
                return fail("paréntesis ')' inesperado (¿falta un valor?)");
            t.type = T_RPAREN;
            p++;
        } else if (strchr("+-*/%^", *p) != NULL) {
            t.type = T_OP;
            if (*p == '*' && p[1] == '*') { t.op = '^'; p += 2; }
            else                          { t.op = *p;  p++;     }
        } else {
            return fail("carácter no reconocido: '%c'", *p);
        }

        if (starts_value && prev_value) {
            Token mul;
            if (prev_type == T_NUM && t.type == T_NUM)
                return fail("falta un operador entre dos números");
            memset(&mul, 0, sizeof mul);
            mul.type = T_OP;
            mul.op   = '*';
            if (n >= max)
                return fail("expresión demasiado larga");
            tok[n++] = mul;
        }
        if (n >= max)
            return fail("expresión demasiado larga");
        tok[n++] = t;

        if (t.type == T_NUM || t.type == T_RPAREN)
            prev_value = 1;
        else if (t.type == T_IDENT)
            prev_value = (lookup_func(t.name) == NULL); /* una función no cierra valor */
        else
            prev_value = 0;
        prev_type = t.type;
    }

    if (n == 0)
        return fail("expresión vacía");
    if (!prev_value)
        return fail("expresión incompleta");
    *ntok = n;
    return 1;
}

/* --------------------------------------------------- notación polaca inversa */

static int prec(char op)
{
    switch (op) {
    case 'u': return 4;                            /* menos unario      */
    case '^': return 5;                            /* más fuerte que u- */
    case '*': case '/': case '%': return 3;
    case '+': case '-': return 2;
    }
    return 0;
}

static int right_assoc(char op) { return op == '^'; }

static int to_rpn(const Token *tok, int n, Token *out, int *nout)
{
    Token stack[MAX_TOKENS];
    int   sp = 0, on = 0;
    int   expect_value = 1;

    for (int i = 0; i < n; i++) {
        Token t = tok[i];
        switch (t.type) {
        case T_NUM:
            out[on++] = t;
            expect_value = 0;
            break;

        case T_IDENT: {
            double dummy;
            if (lookup_const(t.name, &dummy)) {
                out[on++] = t;
                expect_value = 0;
            } else if (lookup_func(t.name) != NULL) {
                if (sp >= MAX_TOKENS)
                    return fail("expresión demasiado anidada");
                stack[sp++] = t;
                expect_value = 1;
            } else {
                return fail("símbolo desconocido: '%s'", t.name);
            }
            break;
        }

        case T_LPAREN:
            if (sp >= MAX_TOKENS)
                return fail("expresión demasiado anidada");
            stack[sp++] = t;
            expect_value = 1;
            break;

        case T_RPAREN:
            while (sp > 0 && stack[sp - 1].type != T_LPAREN)
                out[on++] = stack[--sp];
            if (sp == 0)
                return fail("paréntesis desbalanceados");
            sp--;                                   /* descarta '('            */
            if (sp > 0 && stack[sp - 1].type == T_IDENT &&
                lookup_func(stack[sp - 1].name) != NULL)
                out[on++] = stack[--sp];            /* aplica la función       */
            expect_value = 0;
            break;

        case T_OP:
            if (expect_value) {                     /* operador prefijo        */
                if (t.op == '-') {
                    t.op = 'u';
                    if (sp >= MAX_TOKENS)
                        return fail("expresión demasiado anidada");
                    stack[sp++] = t;                /* prefijo: solo apilar    */
                } else if (t.op == '+') {
                    /* más unario: no hace nada */
                } else {
                    return fail("el operador '%c' no tiene operando a la izquierda", t.op);
                }
            } else {
                while (sp > 0 && stack[sp - 1].type == T_OP &&
                       (prec(stack[sp - 1].op) > prec(t.op) ||
                        (prec(stack[sp - 1].op) == prec(t.op) && !right_assoc(t.op))))
                    out[on++] = stack[--sp];
                if (sp >= MAX_TOKENS)
                    return fail("expresión demasiado anidada");
                stack[sp++] = t;
                expect_value = 1;
            }
            break;
        }
    }

    while (sp > 0) {
        if (stack[sp - 1].type == T_LPAREN)
            return fail("paréntesis desbalanceados");
        out[on++] = stack[--sp];
    }

    *nout = on;
    return 1;
}

/* ------------------------------------------------------------- evaluación */

static int eval_rpn(const Token *rpn, int n, double *result)
{
    double st[MAX_TOKENS];
    int    sp = 0;

    for (int i = 0; i < n; i++) {
        const Token *t = &rpn[i];

        if (t->type == T_NUM) {
            st[sp++] = t->num;
        } else if (t->type == T_IDENT) {
            double v;
            if (lookup_const(t->name, &v)) {
                st[sp++] = v;
            } else {
                const FuncDef *fd = lookup_func(t->name);
                if (fd == NULL)
                    return fail("símbolo desconocido: '%s'", t->name);
                if (sp < 1)
                    return fail("falta el argumento de '%s'", t->name);
                st[sp - 1] = fd->fn(st[sp - 1]);
            }
        } else if (t->type == T_OP) {
            if (t->op == 'u') {
                if (sp < 1)
                    return fail("falta un operando para el signo '-'");
                st[sp - 1] = -st[sp - 1];
                continue;
            }
            if (sp < 2)
                return fail("faltan operandos para el operador '%c'", t->op);
            double b = st[--sp];
            double a = st[--sp];
            switch (t->op) {
            case '+': st[sp++] = a + b; break;
            case '-': st[sp++] = a - b; break;
            case '*': st[sp++] = a * b; break;
            case '/':
                if (b == 0.0)
                    return fail("división por cero");
                st[sp++] = a / b;
                break;
            case '%':
                if (b == 0.0)
                    return fail("módulo por cero");
                st[sp++] = fmod(a, b);
                break;
            case '^': st[sp++] = pow(a, b); break;
            default:
                return fail("operador desconocido '%c'", t->op);
            }
        } else {
            return fail("token inesperado en la expresión");
        }
    }

    if (sp != 1)
        return fail("expresión mal formada");
    *result = st[0];
    return 1;
}

/* API principal: evalúa una expresión completa. */
static int calc_eval(const char *expr, double *out)
{
    Token tok[MAX_TOKENS], rpn[MAX_TOKENS];
    int   ntok = 0, nrpn = 0;

    g_err[0] = '\0';

    if (!tokenize(expr, tok, MAX_TOKENS, &ntok)) return 0;
    if (!to_rpn(tok, ntok, rpn, &nrpn))         return 0;
    if (!eval_rpn(rpn, nrpn, out))              return 0;

    if (isnan(*out))
        return fail("resultado indefinido (dominio no válido)");
    if (isinf(*out))
        return fail("resultado fuera de rango (desbordamiento)");
    return 1;
}

/* --------------------------------------------------------------- salida */

static void format_num(double v, char *buf, size_t n)
{
    if (v == 0.0)                       snprintf(buf, n, "0");          /* evita "-0" */
    else if (v == floor(v) && fabs(v) < 1e15)
                                        snprintf(buf, n, "%.0f", v);
    else                                snprintf(buf, n, "%.12g", v);
}

static void print_result(double v)
{
    char buf[64];
    format_num(v, buf, sizeof buf);
    printf("= %s\n", buf);
}

/* ------------------------------------------------------------- interfaz */

static char *trim(char *s)
{
    while (isspace((unsigned char)*s)) s++;
    char *end = s + strlen(s);
    while (end > s && isspace((unsigned char)end[-1])) *--end = '\0';
    return s;
}

static void print_help(void)
{
    puts("Operadores : + - * / % ^  (o **)  |  paréntesis ( )  |  menos unario -");
    puts("Funciones  : sin cos tan asin acos atan sinh cosh tanh asinh acosh atanh");
    puts("             sqrt cbrt exp ln log(=log10) log2 abs floor ceil round trunc");
    puts("Constantes : pi  tau  e  ans (último resultado)");
    puts("Implicito  : 2pi   3(4+1)   2sin(0.5)   ->  multiplicación");
    puts("Comandos   : deg | rad | ans | help | quit");
    puts("Ejemplos   : 2*sin(pi/6)+1        sqrt(2)^2        log(1000)");
    puts("             -2^2 (=-4)           2^3^2 (=512)");
}

static void repl(void)
{
    static char line[MAX_LINE];

    puts("Calculadora científica (escribe 'help' para la ayuda, 'quit' para salir)");
    for (;;) {
        printf("calc> ");
        fflush(stdout);

        if (fgets(line, sizeof line, stdin) == NULL) {
            putchar('\n');
            break;
        }
        line[strcspn(line, "\n")] = '\0';
        char *in = trim(line);
        if (*in == '\0') continue;

        if (strcmp(in, "quit") == 0 || strcmp(in, "exit") == 0 || strcmp(in, "q") == 0)
            break;
        if (strcmp(in, "help") == 0 || strcmp(in, "?") == 0) { print_help(); continue; }
        if (strcmp(in, "deg") == 0) { g_deg = 1; puts("Modo: grados");    continue; }
        if (strcmp(in, "rad") == 0) { g_deg = 0; puts("Modo: radianes");  continue; }
        if (strcmp(in, "ans") == 0) { print_result(g_ans);                continue; }

        double v;
        if (calc_eval(in, &v)) {
            g_ans = v;
            print_result(v);
        } else {
            printf("Error: %s\n", g_err);
        }
    }
}

int main(int argc, char **argv)
{
    if (argc > 1) {
        /* Une los argumentos:  ./calculadora 2 + 3  ==  ./calculadora "2 + 3" */
        char expr[MAX_LINE] = {0};
        for (int i = 1; i < argc; i++) {
            if (strlen(expr) + strlen(argv[i]) + 2 >= sizeof expr) {
                fprintf(stderr, "Error: expresión demasiado larga\n");
                return 1;
            }
            if (i > 1) strcat(expr, " ");
            strcat(expr, argv[i]);
        }

        double v;
        if (!calc_eval(expr, &v)) {
            fprintf(stderr, "Error: %s\n", g_err);
            return 1;
        }
        print_result(v);
        return 0;
    }

    repl();
    return 0;
}
