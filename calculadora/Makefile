CC      ?= cc
CFLAGS  ?= -std=c11 -O2 -Wall -Wextra -pedantic
LDLIBS  ?= -lm

BIN       = calculadora
ASAN_BIN  = calculadora_asan
SANFLAGS  = -std=c11 -g -O1 -fsanitize=address,undefined -fno-omit-frame-pointer

all: $(BIN)

$(BIN): calculadora.c
	$(CC) $(CFLAGS) -o $@ $< $(LDLIBS)

$(ASAN_BIN): calculadora.c
	$(CC) $(SANFLAGS) -o $@ $< $(LDLIBS)

# Suite de pruebas con valores esperados.
test: $(BIN)
	BIN=./$(BIN) ./run_tests.sh

# Suite bajo AddressSanitizer + UndefinedBehaviorSanitizer.
test-asan: $(ASAN_BIN)
	BIN=./$(ASAN_BIN) ./run_tests.sh

# Fuzzing (crashes, fugas, UB) y test diferencial contra Python.
fuzz: $(ASAN_BIN)
	./fuzz.py 1500 12345 ./$(ASAN_BIN)

diff: $(BIN)
	./diff_test.py 800 7 ./$(BIN)

check: test test-asan diff fuzz

clean:
	rm -f $(BIN) $(ASAN_BIN)

.PHONY: all test test-asan fuzz diff check clean
