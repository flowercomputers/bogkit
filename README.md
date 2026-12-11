> [!CAUTION]
> BogKit is currently available as a research preview! Breaking changes may occur between _ANY_ minor/patch version change under major version 0!
> Read more about breaking changes and [how to use BogKit Beta safely here](./docs/zero.md)

# BogKit

BogKit is an ACID-compliant incremental data runtime.

```rust

```

## Documentation

`cargo doc --open`, then:

- `bogkit` (the crate root): declaring sources and views, and reading and writing them
- `bogkit::stream`: every combinator, what it keeps, and recipes (counts, left join, top-k, secondary keys, things that fall due)
- `bogkit::search`: building a search engine from the parts

Running a store (schema changes and renames, memory, checkpoints, async, read statistics, text search) is covered in [docs/operating.md](./docs/operating.md); its examples run as tests under `cargo test --doc`.
