// The source of lists.wasm, whose DWARF 5 refers to location lists by
// index (DW_FORM_loclistx), as clang writes it:
//
//   clang --target=wasm32 -O2 -gdwarf-5 -fdebug-prefix-map=$PWD=/src \
//     -c lists.c -o /tmp/lists.o
//   wasm-ld --no-entry --export=count /tmp/lists.o -o lists.wasm

__attribute__((noinline)) int step(int x) { return x * 3 + 1; }

int count(int n) {
  int total = 0;
  for (int i = 0; i < n; i++) {
    total += step(i);
  }
  return total;
}
