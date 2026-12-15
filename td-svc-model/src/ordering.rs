//! Stable topological ordering in caller storage. Edges point to dependents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Missing,
    Placed,
    InCycle,
    Blocked,
}

pub struct Node<'a> {
    dependents: &'a [usize],
    missing: bool,
    incoming: usize,
    state: State,
    // The traversal stack is threaded through the nodes it contains.
    seen: bool,
    next: Option<usize>,
}

impl<'a> Node<'a> {
    /// A missing prerequisite disqualifies the unit and cuts its incoming
    /// edges. Its dependents still have to wait for it.
    pub fn new(dependents: &'a [usize], missing: bool) -> Self {
        Self {
            dependents,
            missing,
            incoming: 0,
            state: if missing {
                State::Missing
            } else {
                State::Blocked
            },
            seen: false,
            next: None,
        }
    }
    pub fn state(&self) -> State {
        self.state
    }
}

/// Emit eligible indices in declaration order, then classify the residual.
/// Only edges whose endpoints are both in the table participate.
pub fn resolve(nodes: &mut [Node<'_>], mut start: impl FnMut(usize)) {
    for node in nodes.iter_mut() {
        *node = Node::new(node.dependents, node.missing);
    }
    for i in 0..nodes.len() {
        let Some(edges) = nodes.get(i).map(|n| n.dependents) else {
            continue;
        };
        for &target in edges {
            if let Some(n) = nodes.get_mut(target) {
                n.incoming = n.incoming.saturating_add(1);
            }
        }
    }
    while let Some(i) = nodes
        .iter()
        .position(|n| n.state == State::Blocked && n.incoming == 0)
    {
        let Some(node) = nodes.get_mut(i) else { break };
        node.state = State::Placed;
        start(i);
        for &target in node.dependents {
            if let Some(n) = nodes.get_mut(target) {
                n.incoming = n.incoming.saturating_sub(1);
            }
        }
    }
    for i in 0..nodes.len() {
        if nodes.get(i).is_some_and(|n| n.state == State::Blocked) && reaches_self(nodes, i) {
            if let Some(node) = nodes.get_mut(i) {
                node.state = State::InCycle;
            }
        }
    }
}

fn reaches_self(nodes: &mut [Node<'_>], root: usize) -> bool {
    for node in nodes.iter_mut() {
        node.seen = false;
        node.next = None;
    }
    let mut head = Some(root);
    while let Some(i) = head {
        let Some(node) = nodes.get(i) else { break };
        head = node.next;
        for &target in node.dependents {
            if target == root {
                return true;
            }
            if let Some(n) = nodes.get_mut(target).filter(|n| !n.missing && !n.seen) {
                n.seen = true;
                n.next = head;
                head = Some(target);
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[allow(clippy::indexing_slicing)]
    fn all_three_unit_graphs_agree_with_transitive_closure() {
        for mask in 0..512 {
            let edges: [Vec<usize>; 3] = core::array::from_fn(|i| {
                (0..3).filter(|j| mask & (1 << (3 * i + j)) != 0).collect()
            });
            for missing in 0..8 {
                let absent = |i: usize| missing & (1 << i) != 0;
                let mut graph: [Node; 3] =
                    core::array::from_fn(|i| Node::new(&edges[i], absent(i)));
                let mut reachable = [[false; 3]; 3];
                for (i, targets) in edges.iter().enumerate() {
                    for &j in targets {
                        reachable[i][j] = !absent(j);
                    }
                }
                for k in 0..3 {
                    for i in 0..3 {
                        for j in 0..3 {
                            reachable[i][j] |= reachable[i][k] && reachable[k][j];
                        }
                    }
                }
                resolve(&mut graph, |_| {});
                for (i, node) in graph.iter().enumerate() {
                    let expected = if absent(i) {
                        State::Missing
                    } else if reachable[i][i] {
                        State::InCycle
                    } else if (0..3).any(|j| (absent(j) || reachable[j][j]) && reachable[j][i]) {
                        State::Blocked
                    } else {
                        State::Placed
                    };
                    assert_eq!(
                        node.state(),
                        expected,
                        "edges {mask}, missing {missing}, unit {i}"
                    );
                }
            }
        }
    }

    #[test]
    fn missing_inputs_break_cycles_but_still_block_dependents() {
        let mut graph = [
            Node::new(&[1], true),
            Node::new(&[0, 2], false),
            Node::new(&[], false),
        ];
        resolve(&mut graph, |_| panic!("unexpected start"));
        assert_eq!(
            graph.map(|n| n.state()),
            [State::Missing, State::Blocked, State::Blocked]
        );
    }
    #[test]
    fn declaration_order_is_reconsidered_after_every_start() {
        let mut graph = [
            Node::new(&[], false),
            Node::new(&[0, 0], false),
            Node::new(&[], false),
            Node::new(&[4], false),
            Node::new(&[3, 5], false),
            Node::new(&[], false),
        ];
        for _ in 0..2 {
            let mut starts = Vec::new();
            resolve(&mut graph, |i| starts.push(i));
            assert_eq!(starts, [1, 0, 2]);
            assert!(graph.iter().map(Node::state).eq([
                State::Placed,
                State::Placed,
                State::Placed,
                State::InCycle,
                State::InCycle,
                State::Blocked
            ]));
        }
    }
}
