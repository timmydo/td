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

use core::time::Duration;

/// How long a `tty=` unit waits for its dependencies before starting regardless.
///
/// I5's runtime half. Every other console defence reasons about the GRAPH — the
/// table refuses `requires=`, the plan refuses to skip — and none of them
/// engages when a dependency simply never settles. A console that is waiting
/// indefinitely is a console that is not there, which is the same outcome by a
/// slower route, so its wait is bounded and its ordering is a preference.
pub const CONSOLE_PATIENCE: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// Never started, or waiting out a restart delay.
    Down,
    /// Spawned; for a daemon with `ready=`, not yet probed successfully.
    Starting,
    /// A oneshot that exited 0, or a daemon that is up and (if declared) probed.
    Ready,
    /// Reached a decision that is not success: exited non-zero, failed to
    /// spawn, timed out, or failed its readiness probe. Terminal for ordering
    /// purposes — dependents proceed — but a restarting daemon still retries.
    Failed,
    /// Failed for ordering, still probing this instance.
    Late,
    /// Skipped solely for late readiness, including through strict edges.
    WaitingForProbe,
    /// Too many consecutive fast failures; retried only at the capped interval.
    Held,
    /// Stopped because someone ASKED, over the control socket.
    ///
    /// Distinct from `Failed` because the restart policy must not see it: a
    /// `restart=always` daemon that an operator stopped has to STAY stopped, or
    /// the socket cannot stop anything. It still settles, so a dependent that
    /// was waiting on it proceeds rather than hanging on a decision an operator
    /// already made.
    Stopped,
}

impl Phase {
    /// `after=` waits for a decision. `Down` is unsettled. A failed spawn
    /// sets `Failed` even with a retry pending, so a missing binary cannot
    /// block every dependent through the entire backoff.
    pub fn settled(self) -> bool {
        matches!(
            self,
            Phase::Ready
                | Phase::Failed
                | Phase::Held
                | Phase::Stopped
                | Phase::Late
                | Phase::WaitingForProbe
        )
    }

    /// How `status` names it. Stable strings — this is the socket's output.
    pub fn label(self) -> &'static str {
        match self {
            Phase::Down => "down",
            Phase::Starting => "starting",
            Phase::Ready => "ready",
            Phase::Failed | Phase::Late | Phase::WaitingForProbe => "failed",
            Phase::Held => "held",
            Phase::Stopped => "stopped",
        }
    }
}

impl Phase {
    /// Cleanup and an operator stop both suppress automatic starts.
    pub fn eligible(self, stopping: bool, retry: bool) -> bool {
        !stopping
            && match self {
                Self::Down | Self::Held | Self::WaitingForProbe => true,
                Self::Failed => retry,
                Self::Starting | Self::Ready | Self::Stopped | Self::Late => false,
            }
    }
}

/// Unknown edges have already been handled when the table was ordered.
pub fn settled<'a>(
    mut edges: impl Iterator<Item = &'a str>,
    mut lookup: impl FnMut(&str) -> Option<Phase>,
) -> bool {
    edges.all(|name| lookup(name).is_none_or(Phase::settled))
}

/// Unlike an ordering edge, a strict prerequisite gates on success.
/// A console must remain reachable even after a broken plan.
pub fn failed_requirement<T: AsRef<str>>(
    console: bool,
    requirements: &[T],
    mut lookup: impl FnMut(&str) -> Option<(Phase, bool)>,
) -> Option<&T> {
    if console {
        return None;
    }
    // A permanent failure wins even when a late probe comes first.
    let mut late = None;
    for name in requirements {
        match lookup(name.as_ref()) {
            Some((_, true) | (Phase::Failed | Phase::Held | Phase::Stopped, _)) => {
                return Some(name)
            }
            Some((Phase::Late | Phase::WaitingForProbe, _)) => late = Some(name),
            _ => {}
        }
    }
    late
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Dependency {
    Start,
    Wait,
    WaitForConsole,
    ConsoleTimeout,
}

pub fn dependency(
    forced: bool,
    console: bool,
    elapsed: Duration,
    ready: impl FnOnce() -> bool,
) -> Dependency {
    if forced || ready() {
        Dependency::Start
    } else if !console {
        Dependency::Wait
    } else if elapsed >= CONSOLE_PATIENCE {
        Dependency::ConsoleTimeout
    } else {
        Dependency::WaitForConsole
    }
}

/// Visit dependents before their prerequisites. The cursor counts entries
/// already visited from the end, including any units skipped as down.
pub fn next_to_stop(
    order: &[usize],
    cursor: usize,
    mut live: impl FnMut(usize) -> bool,
) -> Option<(usize, usize)> {
    let remaining = order.get(..order.len().checked_sub(cursor)?)?;
    remaining
        .iter()
        .rev()
        .copied()
        .enumerate()
        .find_map(|(offset, index)| live(index).then_some((index, cursor + offset + 1)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn teardown_walks_the_plan_backwards_without_revisiting_units() {
        let order = [7, 8, 9];
        assert_eq!(next_to_stop(&order, 0, |_| true), Some((9, 1)));
        assert_eq!(next_to_stop(&order, 1, |_| true), Some((8, 2)));
        assert_eq!(next_to_stop(&order, 2, |_| true), Some((7, 3)));
        assert_eq!(next_to_stop(&order, 0, |_| false), None);
        let mut visited = Vec::new();
        assert_eq!(
            next_to_stop(&order, 1, |i| {
                visited.push(i);
                i != 8
            }),
            Some((7, 3))
        );
        assert_eq!(visited, [8, 7]);
        assert_eq!(next_to_stop(&order, order.len(), |_| true), None);
        assert_eq!(next_to_stop(&order, usize::MAX, |_| true), None);
        assert_eq!(next_to_stop(&[], 0, |_| true), None);
    }

    #[test]
    fn ordering_strict_edges_and_console_fallback() {
        use Dependency::*;
        use Phase::*;
        assert_eq!(dependency(true, true, Duration::ZERO, || panic!()), Start);
        assert_eq!(dependency(false, false, Duration::MAX, || false), Wait);
        assert_eq!(
            dependency(
                false,
                true,
                CONSOLE_PATIENCE - Duration::from_nanos(1),
                || false
            ),
            WaitForConsole
        );
        assert_eq!(
            dependency(false, true, CONSOLE_PATIENCE, || false),
            ConsoleTimeout
        );
        assert_eq!(dependency(false, true, CONSOLE_PATIENCE, || true), Start);
        assert!(settled(["missing", "ready"].into_iter(), |name| (name
            == "ready")
            .then_some(Ready)));
        assert!(!settled(["dep"].into_iter(), |_| Some(Starting)));
        let names = ["a", "b"];
        for phase in [Failed, Held, Stopped, Late, WaitingForProbe] {
            assert!(phase.settled());
            assert_eq!(
                failed_requirement(false, &names, |n| (n == "b").then_some((phase, false))),
                Some(&"b")
            );
        }
        assert_eq!(failed_requirement(true, &names, |_| panic!()), None);
        assert_eq!(
            failed_requirement(false, &names, |_| Some((Ready, true))),
            Some(&"a")
        );
        assert!(!Late.eligible(false, true));
        assert!(WaitingForProbe.eligible(false, false));
        assert!(!WaitingForProbe.eligible(true, false));
        assert!(!Failed.eligible(false, false));
        assert!(Failed.eligible(false, true));
        assert!(!Down.eligible(true, true));
        assert!(!Stopped.eligible(false, true));
    }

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
