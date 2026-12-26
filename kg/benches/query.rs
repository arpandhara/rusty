//! Criterion benchmarks for symbol resolution and query traversal.
//!
//! The graph is built in memory from [`kg::testing::synthetic_graph`], so the
//! measurements cover traversal and serialization rather than storage I/O.
//!
//! ```bash
//! cargo bench --bench query
//! cargo bench --bench query -- --quick
//! ```

use std::hint::black_box;

use criterion::{Criterion, criterion_group, criterion_main};
use kg::testing::{SyntheticConfig, synthetic_graph};
use kg::{
    BlastRadiusOptions, NeighborhoodOptions, OverviewOptions, QueryConfig, QueryEngine,
    TraversalDirection,
};

fn engine_graph() -> (kg::MemoryGraph, QueryConfig) {
    // 500 files x 10 functions = 5,000 function nodes.
    let config = SyntheticConfig::rust(500, 10);
    let (graph, _summary) = synthetic_graph("bench", &config).expect("synthetic graph");
    (graph, QueryConfig::default())
}

fn query(c: &mut Criterion) {
    let (graph, config) = engine_graph();
    let query = QueryEngine::new(&graph, config);

    let mut group = c.benchmark_group("query");
    group.sample_size(100);

    group.bench_function("resolve_qualified_symbol", |b| {
        b.iter(|| {
            black_box(
                query
                    .resolve_symbol("fn_499_9")
                    .expect("unique synthetic symbol"),
            )
        });
    });

    group.bench_function("neighborhood_2_hop_5k_nodes", |b| {
        let options = NeighborhoodOptions {
            max_depth: 2,
            direction: TraversalDirection::Both,
            max_nodes: 200,
            ..NeighborhoodOptions::default()
        };
        b.iter(|| {
            black_box(
                query
                    .neighborhood("fn_499_9", options.clone())
                    .expect("neighborhood"),
            )
        });
    });

    let impact = BlastRadiusOptions {
        max_depth: 32,
        max_nodes: 1_000,
        include_structural: false,
    };
    let report = query.blast_radius("fn_499_9", impact.clone()).unwrap();
    assert_eq!(
        report.direct_callers.len() + report.transitive_dependents.len(),
        424
    );
    group.bench_function("blast_radius_424_impacted", |b| {
        b.iter(|| {
            black_box(
                query
                    .blast_radius("fn_499_9", impact.clone())
                    .expect("blast radius"),
            )
        });
    });

    group.bench_function("overview_500_files", |b| {
        let options = OverviewOptions { max_modules: 200 };
        b.iter(|| black_box(query.overview(options.clone()).expect("overview")));
    });

    group.finish();
}

criterion_group!(benches, query);
criterion_main!(benches);
