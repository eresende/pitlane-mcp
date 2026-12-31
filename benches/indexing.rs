/// Benchmarks for `Indexer::index_project` on real-world open-source projects.
///
/// Prerequisites: run `bench/setup.sh` first to clone the benchmark repositories.
use criterion::{criterion_group, criterion_main, BenchmarkId, Criterion, SamplingMode};
use pitlane_mcp::graph::build_navigation_graph;
use pitlane_mcp::indexer::{registry::build_default_registry, Indexer};
use std::{fs, path::Path, time::Duration};

const REPOS: &[(&str, &str)] = &[
    ("ripgrep", "bench/repos/ripgrep"),
    ("fastapi", "bench/repos/fastapi"),
    ("hono", "bench/repos/hono"),
    ("svelte.dev", "bench/repos/svelte.dev"),
    ("redis", "bench/repos/redis"),
    ("leveldb", "bench/repos/leveldb"),
    ("gin", "bench/repos/gin"),
    ("guava", "bench/repos/guava"),
    ("bats", "bench/repos/bats"),
    ("newtonsoft", "bench/repos/newtonsoft"),
    ("rubocop", "bench/repos/rubocop"),
    ("swiftlint", "bench/repos/swiftlint"),
    ("sdwebimage", "bench/repos/sdwebimage"),
    ("laravel", "bench/repos/laravel"),
    ("zls", "bench/repos/zls"),
    ("okhttp", "bench/repos/okhttp"),
    ("roact", "bench/repos/roact"),
    (
        "openzeppelin-contracts",
        "bench/repos/openzeppelin-contracts",
    ),
];

fn bench_index_project(c: &mut Criterion) {
    let mut group = c.benchmark_group("index_project");
    // Flat sampling: each sample is one full index_project call.
    // 15s window gives enough iterations even for the slowest repos (~80ms each).
    group.measurement_time(Duration::from_secs(15));
    group.sample_size(10);
    group.sampling_mode(SamplingMode::Flat);

    for (name, path) in REPOS {
        let repo = Path::new(path);
        if !repo.exists() {
            eprintln!("Skipping '{name}': {path} not found — run bench/setup.sh first");
            continue;
        }

        let indexer = Indexer::new(build_default_registry());
        let excludes: Vec<String> = vec![];

        // Print index stats once (outside the timed loop).
        match indexer.index_project(repo, &excludes) {
            Ok((idx, files)) => println!("[{name}] {files} files, {} symbols", idx.symbol_count()),
            Err(e) => {
                eprintln!("Failed to index {name}: {e}");
                continue;
            }
        }

        group.bench_with_input(
            BenchmarkId::new("index", name),
            &(repo, &excludes),
            |b, (repo, excludes)| {
                b.iter(|| indexer.index_project(repo, excludes).unwrap());
            },
        );
    }

    group.finish();
}

// Keep the caller fixed while growing the candidate set. Indexing and fixture
// construction happen outside the timed loop so this measures graph building.
fn bench_cpp_overloads(c: &mut Criterion) {
    let mut group = c.benchmark_group("cpp_overloads");
    let indexer = Indexer::new(build_default_registry());
    for namespaces in [8, 32, 128] {
        let project = tempfile::tempdir().unwrap();
        for n in 0..namespaces {
            let header = format!(
                "namespace ns{n} {{ inline void work(int) {{}} inline void work(double) {{}} }}"
            );
            fs::write(project.path().join(format!("ns{n}.hpp")), header).unwrap();
        }
        fs::write(
            project.path().join("caller.cpp"),
            "#include \"ns0.hpp\"\nvoid caller() { ns0::work(1); ns0::work(2); ns0::work(3); }",
        )
        .unwrap();
        let (index, _) = indexer.index_project(project.path(), &[]).unwrap();
        group.bench_with_input(
            BenchmarkId::new("graph", namespaces * 2),
            &index,
            |b, index| b.iter(|| build_navigation_graph(index)),
        );
    }
    group.finish();
}

fn bench_cpp_includes(c: &mut Criterion) {
    let mut group = c.benchmark_group("cpp_includes");
    let indexer = Indexer::new(build_default_registry());
    for depth in [128, 1024] {
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        for n in 0..depth {
            let next = (n + 1) % depth;
            fs::write(
                root.join(format!("h{n}.hpp")),
                format!("#include \"h{next}.hpp\"\n"),
            )
            .unwrap();
            fs::write(root.join(format!("other{n}.cpp")), "static void work() {}").unwrap();
        }
        fs::write(root.join("work.hpp"), "inline void work() {}").unwrap();
        fs::write(
            root.join("h0.hpp"),
            "#include \"work.hpp\"\n#include \"h1.hpp\"\n",
        )
        .unwrap();
        let mut caller = String::from("#include \"h0.hpp\"\n");
        for n in 0..64 {
            caller.push_str(&format!("void caller{n}() {{ work(); }}\n"));
        }
        fs::write(root.join("main.cpp"), caller).unwrap();
        let (index, _) = indexer.index_project(root, &[]).unwrap();
        assert_eq!(index.graph.outgoing.len(), 64);
        group.bench_with_input(BenchmarkId::new("graph", depth), &index, |b, index| {
            b.iter(|| build_navigation_graph(index));
        });
    }
    group.finish();
}

criterion_group!(
    benches,
    bench_index_project,
    bench_cpp_overloads,
    bench_cpp_includes
);
criterion_main!(benches);
