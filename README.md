# bogkit

bogkit is a library for incremental dataflow over an (ACID) store. It is currently available in beta.

## repo layout

- at the root of the crate is the core dataflow/storage engine
- `derive/` provides derive macros for more easily constructing valid bogkit programs
- `examples/` includes simple OLTP examples for both derived and procedurally constructed bogkit programs

## docs

`cargo doc --open`, then:

- `bogkit::schema`: declaring sources and views, and reading and writing them
- `bogkit::guide::operators`: every combinator, what it keeps, and recipes (counts, left join, top-k, secondary keys, things that fall due)
- `bogkit::guide::operating`: running a store (schema changes and renames, memory, checkpoints, async, read statistics, text search)

The guides are `docs/*.md`; their examples run as tests under `cargo test --doc`.
