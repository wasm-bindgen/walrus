// The source of cpp_types.wasm, whose types are C++'s, as clang writes
// them:
//
//   clang --target=wasm32 -O0 -gdwarf-4 -fdebug-prefix-map=$PWD=/src \
//     -c cpp_types.cc -o /tmp/cpp_types.o
//   wasm-ld --no-entry --export=run /tmp/cpp_types.o -o cpp_types.wasm

struct Base {
  int x;
};

struct Derived : Base {
  int y;
};

struct Bits {
  unsigned a : 3;
  unsigned b : 5;
  int c;
};

struct Point {
  int x;
  int y;
};

extern "C" int run(int *q) {
  int *p = 0;
  Point point = {1, 2};
  Bits bits = {1, 2, 3};
  Derived d;
  d.x = 1;
  d.y = 2;
  return (p ? *p : 0) + *q + point.x + bits.a + bits.c + d.y;
}

// Its key function is defined in another unit, which has its definition,
// so clang writes only a declaration of it here.
struct Elsewhere {
  virtual int f();
  int z;
};

extern "C" __attribute__((export_name("elsewhere"))) int
elsewhere(Elsewhere e) {
  return e.z;
}

// A type with the name of a Rust one, which is a struct like any other.
template <class T> struct Cell {
  T value;
};

extern "C" __attribute__((export_name("cell"))) int cell(int n) {
  Cell<int> c = {n};
  return c.value;
}
