//! The paged scans of `LayeredGraph` (`vertex_scan_page` / `edge_scan_page`): the pages together
//! hold exactly the elements of `vertices()` / `vertices_by_label()` (`edges()` /
//! `edges_by_label()`), each once and in the same order, for any layer state (untouched base
//! elements, removed, modified, relabeled and added ones), whatever the page size; and a
//! traversal run page by page returns what the unpaged run returns.

use std::sync::Arc;

use graphersal::prelude::*;
use graphersal::storage::{EdgeHandle, GraphStorage, LayeredGraph, PropertyMap, VertexHandle};

const VERTEX_LABELS: [&str; 4] = ["A", "B", "C", "Nobody"];
const EDGE_LABELS: [&str; 4] = ["x", "y", "z", "Nobody"];
const PAGE_SIZES: [usize; 5] = [0, 1, 2, 7, 256];
/// One traversal of the differential, its result shown as text.
type Case = Box<dyn Fn(GraphTraversalSource<&LayeredGraph>) -> String>;

const LIMIT: &str = "traversal.max_materialized_bytes";

/// A small deterministic generator (xorshift64*).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

fn props(n: i64) -> PropertyMap {
    PropertyMap::from([("n", ElementProperty::from(n))])
}

/// A base of `vertices` vertices (labels A, B, C, some with two) and `edges` edges.
fn base(vertices: usize, edges: usize) -> TraversalGraph {
    let mut graph = TraversalGraph::new();
    let handles: Vec<VertexHandle> = (0..vertices)
        .map(|i| {
            let mut labels = vec![VERTEX_LABELS[i % 3].into()];
            if i % 5 == 0 {
                labels.push(VERTEX_LABELS[(i + 1) % 3].into());
            }
            graph
                .insert_vertex(None, labels, props(i as i64))
                .expect("vertex")
        })
        .collect();
    for j in 0..edges {
        graph
            .insert_edge(
                None,
                Some(EDGE_LABELS[j % 3].into()),
                handles[j % vertices],
                handles[(j * 7 + 1) % vertices],
                props(j as i64),
            )
            .expect("edge");
    }
    graph
}

/// A layer over `base(vertices, edges)` with `ops` random writes (a refused write is skipped).
fn random_layer(seed: u64, vertices: usize, edges: usize, ops: usize) -> LayeredGraph {
    let mut layer = LayeredGraph::over(Arc::new(base(vertices, edges))).expect("layer");
    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    for _ in 0..ops {
        let vs: Vec<_> = layer.vertices().expect("vertices").collect();
        let es: Vec<_> = layer.edges().expect("edges").collect();
        match rng.below(9) {
            0 if !vs.is_empty() => {
                let _ = layer.drop_vertex(vs[rng.below(vs.len())]);
            }
            1 if !es.is_empty() => {
                let _ = layer.drop_edge(es[rng.below(es.len())]);
            }
            2 if !vs.is_empty() => {
                let _ = layer.set_vertex_property(
                    vs[rng.below(vs.len())],
                    "n".into(),
                    (rng.below(1000) as i64).into(),
                );
            }
            3 if !vs.is_empty() => {
                let label = VERTEX_LABELS[rng.below(3)];
                let _ = layer.add_vertex_label(vs[rng.below(vs.len())], label.into());
            }
            4 if !vs.is_empty() => {
                let label = VERTEX_LABELS[rng.below(3)];
                let _ = layer.remove_vertex_label(vs[rng.below(vs.len())], label);
            }
            5 if !es.is_empty() => {
                let label = EDGE_LABELS[rng.below(3)];
                let _ = layer.set_edge_label(es[rng.below(es.len())], label.into());
            }
            6 | 7 => {
                let label = VERTEX_LABELS[rng.below(3)];
                let _ = layer.insert_vertex(None, vec![label.into()], props(rng.below(50) as i64));
            }
            _ if vs.len() > 1 => {
                let label = EDGE_LABELS[rng.below(3)];
                let _ = layer.insert_edge(
                    None,
                    Some(label.into()),
                    vs[rng.below(vs.len())],
                    vs[rng.below(vs.len())],
                    props(rng.below(50) as i64),
                );
            }
            _ => {}
        }
    }
    layer
}

/// Every page of a scan with `max` per page: the elements in order, after checking the page
/// contract (at most `max`, a full page before the next one, no empty page that is not last).
fn collect<T: Copy>(
    max: usize,
    mut page: impl FnMut(usize, usize, &mut Vec<T>) -> Option<usize>,
) -> Vec<T> {
    let mut all = Vec::new();
    let mut cursor = 0;
    let mut pages = 0;
    loop {
        let mut out = Vec::new();
        let next = page(cursor, max, &mut out);
        assert!(
            out.len() <= max.max(1),
            "page of {} for max {max}",
            out.len()
        );
        all.extend(out.iter().copied());
        pages += 1;
        assert!(pages < 100_000, "the scan does not end");
        match next {
            Some(next) => {
                assert_eq!(out.len(), max.max(1), "a page before the last is full");
                cursor = next;
            }
            None => return all,
        }
    }
}

fn check_layer(layer: &LayeredGraph, context: &str) {
    for max in PAGE_SIZES {
        let paged = collect(max, |c, m, out| {
            layer.vertex_scan_page(None, c, m, out).expect("page")
        });
        let all: Vec<_> = layer.vertices().expect("vertices").collect();
        assert_eq!(paged, all, "vertices, max {max}, {context}");
        let paged = collect(max, |c, m, out| {
            layer.edge_scan_page(None, c, m, out).expect("page")
        });
        let all: Vec<_> = layer.edges().expect("edges").collect();
        assert_eq!(paged, all, "edges, max {max}, {context}");
        for label in VERTEX_LABELS {
            let paged = collect(max, |c, m, out| {
                layer
                    .vertex_scan_page(Some(label), c, m, out)
                    .expect("page")
            });
            let all: Vec<_> = layer.vertices_by_label(label).expect("by label").collect();
            assert_eq!(paged, all, "vertices :{label}, max {max}, {context}");
        }
        for label in EDGE_LABELS {
            let paged = collect(max, |c, m, out| {
                layer.edge_scan_page(Some(label), c, m, out).expect("page")
            });
            let all: Vec<_> = layer.edges_by_label(label).expect("by label").collect();
            assert_eq!(paged, all, "edges :{label}, max {max}, {context}");
        }
    }
}

#[test]
fn an_empty_layer_pages_like_its_iterators() {
    let layer = LayeredGraph::over(Arc::new(base(40, 90))).expect("layer");
    check_layer(&layer, "untouched");
    let empty = LayeredGraph::default();
    check_layer(&empty, "empty base");
}

#[test]
fn random_layers_page_like_their_iterators() {
    for seed in 1..=60_u64 {
        let ops = (seed as usize % 6) * 12;
        let layer = random_layer(seed, 30 + (seed as usize % 20), 70, ops);
        check_layer(&layer, &format!("seed {seed}, {ops} writes"));
    }
}

#[test]
fn a_layer_of_added_elements_only_pages_through_its_delta() {
    let mut layer = LayeredGraph::default();
    let vs: Vec<_> = (0..20)
        .map(|i| {
            layer
                .insert_vertex(None, vec![VERTEX_LABELS[i % 3].into()], props(i as i64))
                .expect("vertex")
        })
        .collect();
    for j in 0..30 {
        layer
            .insert_edge(
                None,
                Some(EDGE_LABELS[j % 3].into()),
                vs[j % 20],
                vs[(j * 3 + 1) % 20],
                props(j as i64),
            )
            .expect("edge");
    }
    check_layer(&layer, "delta only");
    // Remove all of the base's elements: only the delta is left.
    let mut layer = random_layer(7, 25, 40, 0);
    let all: Vec<_> = layer.vertices().expect("vertices").collect();
    for v in all {
        layer.drop_vertex(v).expect("drop");
    }
    layer
        .insert_vertex(None, vec!["A".into()], props(1))
        .expect("vertex");
    check_layer(&layer, "base emptied");
}

/// The result (or the error) of a run as text.
fn shown<T: std::fmt::Debug, E: std::fmt::Debug>(result: Result<T, E>) -> String {
    format!("{result:?}")
}

#[test]
fn a_paged_traversal_equals_the_unpaged_one_on_a_layer() {
    for seed in [3_u64, 11, 29] {
        let layer = random_layer(seed, 900, 2_500, 200);
        let run = |limited: bool, f: &dyn Fn(GraphTraversalSource<&LayeredGraph>) -> String| {
            let g = GraphTraversalSource::new(&layer);
            f(if limited { g.with(LIMIT, 1_000_000) } else { g })
        };
        let cases: [(&str, Case); 6] = [
            ("v().count()", Box::new(|g| shown(g.v(None).count().next()))),
            (
                "v().values(n).sum()",
                Box::new(|g| shown(g.v(None).values("n").sum().next())),
            ),
            (
                "v(A).has(n).count()",
                Box::new(|g| {
                    shown(
                        g.v(None)
                            .has_label("A")
                            .has_p("n", P::Gt(100))
                            .count()
                            .next(),
                    )
                }),
            ),
            ("e().count()", Box::new(|g| shown(g.e(None).count().next()))),
            (
                "e(x).has(n).count()",
                Box::new(|g| {
                    shown(
                        g.e(None)
                            .has_label("x")
                            .has_p("n", P::Lt(25))
                            .count()
                            .next(),
                    )
                }),
            ),
            (
                "v().values(n).to_list()",
                Box::new(|g| shown(g.v(None).values("n").to_list())),
            ),
        ];
        for (name, case) in &cases {
            assert_eq!(run(true, case), run(false, case), "{name}, seed {seed}");
        }
    }
}

#[test]
fn handles_of_both_kinds_come_back_from_a_page() {
    // Keep the handle types in the test's vocabulary: a page holds the layer's own handles.
    let layer = random_layer(5, 20, 30, 20);
    let mut vs = Vec::new();
    layer
        .vertex_scan_page(None, 0, 1000, &mut vs)
        .expect("page");
    let mut es = Vec::new();
    layer.edge_scan_page(None, 0, 1000, &mut es).expect("page");
    let _: &[graphersal::storage::LayeredVertex] = &vs;
    let _: &[graphersal::storage::LayeredEdge] = &es;
    let _ = (
        std::mem::size_of::<VertexHandle>(),
        std::mem::size_of::<EdgeHandle>(),
    );
}
