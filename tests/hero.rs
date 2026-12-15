//! Runs `examples/hero.rs`: `cargo test` builds examples without running
//! them, so its asserts would otherwise never be checked.

include!("../examples/hero.rs");

#[test]
fn the_hero_example_runs() {
    main().unwrap();
}
