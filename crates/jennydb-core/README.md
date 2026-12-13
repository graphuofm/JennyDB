# jennydb-core

The object model of [JennyDB](https://github.com/graphuofm/JennyDB), Git-style versioned
memory for AI agents inside Postgres: canonical encoding, BLAKE3 object ids,
content-defined chunking, compression and JSON splitting.

This crate does no IO. It exists so that other implementations of the JennyDB format
can be checked against it; the byte format is fixed by the test vectors in
[`testdata/vectors`](https://github.com/graphuofm/JennyDB/tree/main/testdata/vectors).

To use JennyDB itself, install the `jennydb` command line or the Python package
(`pip install jennydb`); see the [repository](https://github.com/graphuofm/JennyDB).

Source-available under the Functional Source License 1.1 (FSL-1.1-ALv2): free to use
and modify, not to be resold as a competing product. Each release becomes Apache-2.0
after two years.
