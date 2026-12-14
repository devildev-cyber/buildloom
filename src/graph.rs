//! The action graph: data edges derived from generated inputs, order edges
//! from `after`. Only data edges carry content; both gate scheduling.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap, HashMap};
use std::fmt;

use crate::manifest::{ActionId, Manifest};
use crate::path::WorkspacePath;

/// Index of an action in the graph. Indices follow action-name order, so
/// every traversal that iterates indices in order is deterministic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NodeIx(usize);

impl NodeIx {
    pub fn index(self) -> usize {
        self.0
    }
}

/// An edge from a consumer to one of its predecessors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dependency {
    pub node: NodeIx,
    /// Files produced by `node` that the consumer declares as inputs.
    pub data_paths: Vec<WorkspacePath>,
    /// True if the consumer names `node` (directly or via an alias) in `after`.
    pub order: bool,
}

impl Dependency {
    pub fn is_data(&self) -> bool {
        !self.data_paths.is_empty()
    }
}

#[derive(Debug, Clone)]
pub struct ActionGraph {
    nodes: Vec<ActionId>,
    index: HashMap<ActionId, NodeIx>,
    dependencies: Vec<Vec<Dependency>>,
    dependents: Vec<Vec<NodeIx>>,
}

/// A dependency cycle, as a path in dependency direction: each step's
/// `from` depends on its `to`, and the last step returns to the first `from`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cycle {
    pub steps: Vec<CycleStep>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CycleStep {
    pub from: ActionId,
    pub to: ActionId,
    pub data_paths: Vec<WorkspacePath>,
    pub order: bool,
}

impl fmt::Display for Cycle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, step) in self.steps.iter().enumerate() {
            if i == 0 {
                write!(f, "{}", step.from)?;
            }
            let mut labels: Vec<String> = step
                .data_paths
                .iter()
                .map(|p| format!("input {p}"))
                .collect();
            if step.order {
                labels.push("after".to_owned());
            }
            write!(f, " -[{}]-> {}", labels.join(", "), step.to)?;
        }
        Ok(())
    }
}

impl ActionGraph {
    /// Builds the graph from a validated manifest. Fails only on cycles.
    pub fn build(manifest: &Manifest) -> Result<Self, Cycle> {
        let nodes: Vec<ActionId> = manifest.actions().map(|a| a.id.clone()).collect();
        debug_assert!(nodes.windows(2).all(|w| w[0] < w[1]));
        let index: HashMap<ActionId, NodeIx> = nodes
            .iter()
            .enumerate()
            .map(|(i, id)| (id.clone(), NodeIx(i)))
            .collect();

        let mut dependencies = Vec::with_capacity(nodes.len());
        for action in manifest.actions() {
            let mut by_node: BTreeMap<NodeIx, Dependency> = BTreeMap::new();
            for (_, path) in action.declared_inputs() {
                if let Some(producer) = manifest.producer_of(path) {
                    let node = index[producer];
                    by_node
                        .entry(node)
                        .or_insert_with(|| Dependency {
                            node,
                            data_paths: Vec::new(),
                            order: false,
                        })
                        .data_paths
                        .push(path.clone());
                }
            }
            let ordered = manifest
                .resolve_targets(action.after.iter().map(String::as_str))
                .expect("`after` references are validated");
            for id in ordered {
                let node = index[&id];
                by_node
                    .entry(node)
                    .or_insert_with(|| Dependency {
                        node,
                        data_paths: Vec::new(),
                        order: false,
                    })
                    .order = true;
            }
            dependencies.push(by_node.into_values().collect::<Vec<_>>());
        }

        let mut dependents = vec![Vec::new(); nodes.len()];
        for (consumer, deps) in dependencies.iter().enumerate() {
            for dep in deps {
                dependents[dep.node.0].push(NodeIx(consumer));
            }
        }

        let graph = Self {
            nodes,
            index,
            dependencies,
            dependents,
        };
        match graph.find_cycle() {
            Some(cycle) => Err(cycle),
            None => Ok(graph),
        }
    }

    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    pub fn id(&self, node: NodeIx) -> &ActionId {
        &self.nodes[node.0]
    }

    pub fn node(&self, id: &ActionId) -> Option<NodeIx> {
        self.index.get(id).copied()
    }

    pub fn nodes(&self) -> impl Iterator<Item = NodeIx> + '_ {
        (0..self.nodes.len()).map(NodeIx)
    }

    /// Predecessors of `node`, sorted by index.
    pub fn dependencies(&self, node: NodeIx) -> &[Dependency] {
        &self.dependencies[node.0]
    }

    /// Successors of `node`, sorted by index.
    pub fn dependents(&self, node: NodeIx) -> &[NodeIx] {
        &self.dependents[node.0]
    }

    /// Topological order of the whole graph (dependencies first). Ties are
    /// broken by name, so the order is deterministic.
    pub fn topological_order(&self) -> Vec<NodeIx> {
        let all = vec![true; self.nodes.len()];
        self.order_subset(&all)
    }

    /// The requested nodes and all their transitive predecessors, in
    /// topological order.
    pub fn closure(&self, roots: impl IntoIterator<Item = NodeIx>) -> Vec<NodeIx> {
        let mut included = vec![false; self.nodes.len()];
        let mut stack: Vec<NodeIx> = roots.into_iter().collect();
        while let Some(node) = stack.pop() {
            if std::mem::replace(&mut included[node.0], true) {
                continue;
            }
            stack.extend(self.dependencies[node.0].iter().map(|d| d.node));
        }
        self.order_subset(&included)
    }

    /// Kahn's algorithm restricted to `included`. Predecessors of an
    /// included node are always included (callers pass closed sets).
    fn order_subset(&self, included: &[bool]) -> Vec<NodeIx> {
        let mut remaining: Vec<usize> = self
            .dependencies
            .iter()
            .map(|deps| deps.iter().filter(|d| included[d.node.0]).count())
            .collect();
        let mut ready: BinaryHeap<Reverse<NodeIx>> = self
            .nodes()
            .filter(|n| included[n.0] && remaining[n.0] == 0)
            .map(Reverse)
            .collect();
        let mut order = Vec::new();
        while let Some(Reverse(node)) = ready.pop() {
            order.push(node);
            for &next in &self.dependents[node.0] {
                if included[next.0] {
                    remaining[next.0] -= 1;
                    if remaining[next.0] == 0 {
                        ready.push(Reverse(next));
                    }
                }
            }
        }
        order
    }

    /// Finds a cycle with an iterative DFS over dependency edges.
    fn find_cycle(&self) -> Option<Cycle> {
        #[derive(Clone, Copy, PartialEq)]
        enum Mark {
            Unvisited,
            OnStack,
            Done,
        }
        let mut marks = vec![Mark::Unvisited; self.nodes.len()];
        for start in self.nodes() {
            if marks[start.0] != Mark::Unvisited {
                continue;
            }
            // (node, index of the next dependency to explore)
            let mut stack: Vec<(NodeIx, usize)> = vec![(start, 0)];
            marks[start.0] = Mark::OnStack;
            while let Some(&mut (node, ref mut next)) = stack.last_mut() {
                let deps = &self.dependencies[node.0];
                if *next == deps.len() {
                    marks[node.0] = Mark::Done;
                    stack.pop();
                    continue;
                }
                let dep = &deps[*next];
                *next += 1;
                match marks[dep.node.0] {
                    Mark::Unvisited => {
                        marks[dep.node.0] = Mark::OnStack;
                        stack.push((dep.node, 0));
                    }
                    Mark::OnStack => {
                        let begin = stack
                            .iter()
                            .position(|&(n, _)| n == dep.node)
                            .expect("on-stack node is on the stack");
                        let steps = stack[begin..]
                            .iter()
                            .map(|&(from, explored)| {
                                // The edge taken from `from` is the last one explored.
                                let edge = &self.dependencies[from.0][explored - 1];
                                CycleStep {
                                    from: self.id(from).clone(),
                                    to: self.id(edge.node).clone(),
                                    data_paths: edge.data_paths.clone(),
                                    order: edge.order,
                                }
                            })
                            .collect();
                        return Some(Cycle { steps });
                    }
                    Mark::Done => {}
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest;
    use proptest::prelude::*;

    fn manifest_with(targets: &str) -> Manifest {
        let text =
            format!("[workspace]\nmanifest_version = 1\noutput_roots = [\"out\"]\n{targets}");
        manifest::parse(&text).unwrap()
    }

    fn names(graph: &ActionGraph, nodes: &[NodeIx]) -> Vec<String> {
        nodes.iter().map(|&n| graph.id(n).to_string()).collect()
    }

    const CHAIN: &str = r#"
        [targets.gen]
        command = ["gen"]
        outputs = ["out/gen.h"]
        [targets.obj]
        command = ["cc"]
        inputs = ["src/a.c"]
        implicit_inputs = ["out/gen.h"]
        outputs = ["out/a.o"]
        [targets.app]
        command = ["ld"]
        inputs = ["out/a.o"]
        outputs = ["out/app"]
        [targets.lint]
        command = ["lint"]
        outputs = []
        after = ["gen"]
        [targets.all]
        alias = ["app", "lint"]
    "#;

    #[test]
    fn data_and_order_edges() {
        let m = manifest_with(CHAIN);
        let g = ActionGraph::build(&m).unwrap();
        let obj = g.node(&ActionId::new("obj")).unwrap();
        let deps = g.dependencies(obj);
        assert_eq!(deps.len(), 1);
        assert_eq!(g.id(deps[0].node).as_str(), "gen");
        assert_eq!(deps[0].data_paths[0].as_str(), "out/gen.h");
        assert!(!deps[0].order);

        let lint = g.node(&ActionId::new("lint")).unwrap();
        let deps = g.dependencies(lint);
        assert_eq!(deps.len(), 1);
        assert!(deps[0].order && !deps[0].is_data());
    }

    #[test]
    fn topological_order_is_deterministic() {
        let g = ActionGraph::build(&manifest_with(CHAIN)).unwrap();
        let order = g.topological_order();
        assert_eq!(names(&g, &order), vec!["gen", "lint", "obj", "app"]);
    }

    #[test]
    fn closure_contains_only_predecessors() {
        let m = manifest_with(CHAIN);
        let g = ActionGraph::build(&m).unwrap();
        let app = g.node(&ActionId::new("app")).unwrap();
        assert_eq!(names(&g, &g.closure([app])), vec!["gen", "obj", "app"]);
    }

    #[test]
    fn self_cycle_through_after() {
        let m = manifest_with(
            r#"
            [targets.a]
            command = ["x"]
            outputs = []
            after = ["a"]
        "#,
        );
        let cycle = ActionGraph::build(&m).unwrap_err();
        assert_eq!(cycle.to_string(), "a -[after]-> a");
    }

    #[test]
    fn mixed_cycle_reports_exact_path() {
        let m = manifest_with(
            r#"
            [targets.calc]
            command = ["ld"]
            inputs = ["out/libcore.so"]
            outputs = ["out/calc"]
            [targets.libcore]
            command = ["ld"]
            outputs = ["out/libcore.so"]
            after = ["calc"]
        "#,
        );
        let cycle = ActionGraph::build(&m).unwrap_err();
        assert_eq!(
            cycle.to_string(),
            "calc -[input out/libcore.so]-> libcore -[after]-> calc"
        );
    }

    /// Builds a manifest from an edge list where edge (c, p) means action
    /// `n{c}` consumes `out/n{p}`.
    fn edges_manifest(n: usize, edges: &[(usize, usize)]) -> Manifest {
        let mut text = String::new();
        for node in 0..n {
            let inputs: Vec<String> = edges
                .iter()
                .filter(|(c, _)| *c == node)
                .map(|(_, p)| format!("\"out/n{p:02}\""))
                .collect();
            text.push_str(&format!(
                "[targets.n{node:02}]\ncommand = [\"x\"]\ninputs = [{}]\noutputs = [\"out/n{node:02}\"]\n",
                inputs.join(", ")
            ));
        }
        manifest_with(&text)
    }

    fn reachable(n: usize, edges: &[(usize, usize)], from: usize, to: usize) -> bool {
        let mut seen = vec![false; n];
        let mut stack = vec![from];
        while let Some(x) = stack.pop() {
            for &(c, p) in edges {
                if c == x && !seen[p] {
                    if p == to {
                        return true;
                    }
                    seen[p] = true;
                    stack.push(p);
                }
            }
        }
        false
    }

    proptest! {
        #[test]
        fn cycle_detection_matches_reachability(
            n in 1usize..8,
            raw_edges in prop::collection::vec((0usize..8, 0usize..8), 0..16),
        ) {
            let mut edges: Vec<(usize, usize)> = raw_edges
                .into_iter()
                .filter(|&(c, p)| c < n && p < n && c != p)
                .collect();
            edges.sort();
            edges.dedup();
            let has_cycle = (0..n).any(|x| reachable(n, &edges, x, x));
            let manifest = edges_manifest(n, &edges);
            match ActionGraph::build(&manifest) {
                Ok(graph) => {
                    prop_assert!(!has_cycle);
                    let order = graph.topological_order();
                    prop_assert_eq!(order.len(), n);
                    let position: HashMap<NodeIx, usize> =
                        order.iter().enumerate().map(|(i, &x)| (x, i)).collect();
                    for node in graph.nodes() {
                        for dep in graph.dependencies(node) {
                            prop_assert!(position[&dep.node] < position[&node]);
                        }
                    }
                }
                Err(cycle) => {
                    prop_assert!(has_cycle);
                    // The reported path is a real cycle in the edge list.
                    let first = &cycle.steps[0].from;
                    prop_assert_eq!(&cycle.steps.last().unwrap().to, first);
                    for step in &cycle.steps {
                        let c: usize = step.from.as_str()[1..].parse().unwrap();
                        let p: usize = step.to.as_str()[1..].parse().unwrap();
                        prop_assert!(edges.contains(&(c, p)));
                    }
                }
            }
        }
    }
}
