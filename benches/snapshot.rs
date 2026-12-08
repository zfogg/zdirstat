#![feature(test)]

extern crate test;

use std::{hint::black_box, path::Path};
use test::Bencher;

#[path = "../tests/support/snapshot.rs"]
mod fixture;

#[bench]
fn build_seed_snapshot(bencher: &mut Bencher) {
    bencher.iter(|| fixture::snapshot(black_box(Path::new("seed"))));
}
