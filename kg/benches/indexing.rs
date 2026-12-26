//! Criterion benchmarks for cold indexing and incremental updates.
//!
//! The fixture is generated deterministically by [`kg::testing`]. Run with:
//!
//! ```bash
//! cargo bench --bench indexing
//! cargo bench --bench indexing -- --quick   # fast smoke run
//! ```

use std::hint::black_box;

use criterion::{Criterion, criterion_group, criterion_main};
use kg::testing::{SyntheticConfig, write_repository};
use kg::{Engine, EngineConfig};
use tempfile::TempDir;

fn fixture() -> (TempDir, SyntheticConfig) {
    let repo = tempfile::tempdir().expect("fixture temp dir");
    // 100 files x 25 functions is roughly 10k source lines.
    let config = SyntheticConfig::rust(100, 25);
    write_repository(repo.path(), &config).expect("write synthetic repository");
    (repo, config)
}

fn cold_index(c: &mut Criterion) {
    let (repo, _config) = fixture();
    let mut group = c.benchmark_group("indexing");
    group.sample_size(10);

    group.bench_function("cold_index_10k_loc", |b| {
        b.iter(|| {
            let store = tempfile::tempdir().expect("store temp dir");
            let config = EngineConfig {
                store_dir: store.path().to_path_buf(),
                ..EngineConfig::default()
            };
            let mut engine = Engine::open_with_config(repo.path(), config).expect("open engine");
            black_box(engine.index_repository().expect("index repository"))
        });
    });

    group.finish();
}

fn incremental(c: &mut Criterion) {
    let (repo, _config) = fixture();
    let store = tempfile::tempdir().expect("store temp dir");
    let config = EngineConfig {
        store_dir: store.path().to_path_buf(),
        ..EngineConfig::default()
    };
    let mut engine = Engine::open_with_config(repo.path(), config).expect("open engine");
    engine.index_repository().expect("initial index");

    let file = "src/rust/mod_0.rs";
    let original = std::fs::read_to_string(repo.path().join(file)).unwrap();
    assert_eq!(original.matches("pub fn ").count(), 25);
    let edited = original.replacen("    0\n", "    1\n", 1);
    assert_ne!(original, edited);
    let mut use_edited = false;

    let mut group = c.benchmark_group("incremental");
    group.sample_size(50);

    group.bench_function("one_function_body_changed", |b| {
        b.iter(|| {
            use_edited = !use_edited;
            let source = if use_edited { &edited } else { &original };
            std::fs::write(repo.path().join(file), source).expect("write changed file");
            black_box(engine.update_file(file).expect("incremental update"))
        });
    });

    group.bench_function("hash_gated_noop", |b| {
        b.iter(|| black_box(engine.update_file(file).expect("hash-gated update")));
    });

    group.finish();
}

criterion_group!(benches, cold_index, incremental);
criterion_main!(benches);
