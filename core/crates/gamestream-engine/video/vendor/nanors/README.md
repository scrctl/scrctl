# nanors

The source files in this directory are a subset of
[ursoid-tech/nanors at 5c1685d972b1b8c9d1d11891d13b446b38d37415](https://github.com/ursoid-tech/nanors/tree/5c1685d972b1b8c9d1d11891d13b446b38d37415).
Joseph Calderon distributes them under the [MIT license](LICENSE).

Only the 8-bit Reed–Solomon implementation and its required OBL files are
included. The crate builds them in GameStream mode and prefixes the C symbols
to avoid collisions when linking a client with other native libraries.

The only local source change is trimming trailing spaces from five array
declarations in `deps/obl/gf2_8_tables.h`.
